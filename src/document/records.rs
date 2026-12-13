//! Native record bounds over the physical rows retained for editor positions.

use std::{
    borrow::Cow,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, TryLockError,
    },
    time::Duration,
};

use crate::{
    codec::{
        records::{checksum_end, declared_trailer, verified_trailer},
        ByteOffset, LineAnalysis, SkipReason,
    },
    ctx::{analyze, Ctx},
};

use super::{content_lines, Line, LineNo, LineRange};

#[derive(Clone, Copy)]
struct Extent {
    first: usize,
    last: usize,
    // An unbounded DATA tail contributes no more provable fields after its first row.
    opaque_tail: bool,
}

impl Extent {
    fn single(row: usize) -> Self {
        Self {
            first: row,
            last: row,
            opaque_tail: false,
        }
    }
}

#[derive(Default)]
struct Partition {
    // A private range copy can start inside the document.
    start: usize,
    next: usize,
    extended: Vec<Extent>,
    lookahead: Option<usize>,
    byte_starts: Vec<usize>,
    #[cfg(test)]
    trailer_observer: Option<Box<dyn Fn(usize) + Send>>,
}

impl Partition {
    fn invalidate_from(&mut self, changed: usize) {
        let first = self
            .lookahead
            .take()
            .map_or(changed, |start| start.min(changed));
        let retain = self.extended.partition_point(|record| record.last < first);
        self.next = self.next.min(first);
        if let Some(record) = self.extended.get(retain) {
            self.next = self.next.min(record.first);
        }
        self.extended.truncate(retain);
        self.byte_starts.truncate(first.saturating_add(1));
    }

    fn bounded_last(
        &mut self,
        first: usize,
        lines: &[Arc<Line>],
        limit: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Option<usize> {
        #[cfg(test)]
        if let Some(observer) = &self.trailer_observer {
            observer(first);
        }
        let line = &lines[first];
        let header = &line.bytes[..line.bytes.len().min(limit)];
        let (offset, separator) = declared_trailer(header)?;
        let (last, column) = if offset < line.bytes.len() {
            (first, offset)
        } else {
            if first + 1 == lines.len() {
                return None;
            }
            self.lookahead.get_or_insert(first);
            if self.byte_starts.is_empty() {
                self.byte_starts.push(0);
            }
            // Grow once per row even if many bad BodyLength declarations look ahead.
            while self.byte_starts.len() <= first {
                self.push_start(lines, cancelled)?;
            }
            let target = self.byte_starts[first].checked_add(offset)?;
            while *self.byte_starts.last()? <= target && self.byte_starts.len() < lines.len() {
                self.push_start(lines, cancelled)?;
            }
            let row = self.byte_starts.partition_point(|&start| start <= target) - 1;
            (row, target - self.byte_starts[row])
        };
        let row = &lines[last];
        (checksum_end(&row.bytes, column, separator) == Some(row.bytes.len())).then_some(last)
    }

    fn push_start(&mut self, lines: &[Arc<Line>], cancelled: &impl Fn() -> bool) -> Option<()> {
        if cancelled() {
            return None;
        }
        let line = &lines[self.byte_starts.len() - 1];
        let end = self.byte_starts.last()?.checked_add(line.bytes.len())?;
        self.byte_starts.push(end.checked_add(line.ending().len())?);
        Some(())
    }

    fn scan_record(
        &mut self,
        first: usize,
        lines: &[Arc<Line>],
        ctx: &Ctx,
        cancelled: &impl Fn() -> bool,
    ) -> Extent {
        let single = Extent::single(first);
        let line = &lines[first];
        let limit = ctx.line_bytes as usize;
        let prefix = &line.bytes[..line.bytes.len().min(limit)];
        if line.bytes.len() <= limit
            && (verified_trailer(prefix).is_some() || !ctx.may_contain_data(prefix))
        {
            return single;
        }
        if first + 1 >= content_lines(lines) {
            // An append after the last LF can complete this record without editing its first row.
            self.lookahead.get_or_insert(first);
            return single;
        }
        let cached = line.analysis_if_cached();
        let fresh;
        let analysis = match cached.as_deref() {
            Some(existing) => existing,
            None => {
                fresh = analyze(&line.bytes, ctx);
                &fresh
            }
        };
        let bound = self.bounded_last(first, lines, limit, cancelled);
        let carries_data = match analysis {
            LineAnalysis::Message(message) => {
                let open_scalar = message.fields.last().is_some_and(|field| {
                    let end = field.value_end().index();
                    let checksum = field.tag == crate::tag::CHECK_SUM
                        && field.value(&line.bytes).len() == 3
                        && field.value(&line.bytes).iter().all(u8::is_ascii_digit);
                    end == line.bytes.len() && !checksum
                });
                message.has_uncertain_data()
                    || (bound.is_some() || open_scalar)
                        && message.fields.iter().any(|field| message.is_data(field))
            }
            LineAnalysis::Skipped(_) => bound.is_some(),
            _ => false,
        };
        if !carries_data {
            return single;
        }
        self.lookahead.get_or_insert(first);
        let (last, opaque_tail) = match bound {
            Some(last) => {
                // A competing frame can own the trailer that the damaged length refers to.
                let competing = (first + 1..=last)
                    .take_while(|_| !cancelled())
                    .find(|&row| {
                        self.bounded_last(row, lines, limit, cancelled)
                            .is_some_and(|end| end >= last)
                    });
                (
                    competing.map_or(last, |start| start - 1),
                    competing.is_some(),
                )
            }
            None => {
                let next = (first + 1..lines.len())
                    .take_while(|_| !cancelled())
                    .find(|&row| self.bounded_last(row, lines, limit, cancelled).is_some());
                (next.unwrap_or(lines.len()) - 1, true)
            }
        };
        Extent {
            first,
            last,
            opaque_tail,
        }
    }

    fn containing(
        &mut self,
        wanted: usize,
        lines: &[Arc<Line>],
        ctx: &Ctx,
        cancelled: &impl Fn() -> bool,
    ) -> Option<Extent> {
        if wanted < self.start {
            *self = Self::default();
        }
        while self.next <= wanted {
            if cancelled() {
                return None;
            }
            let first = self.next;
            let extent = self.scan_record(first, lines, ctx, cancelled);
            if cancelled() {
                return None;
            }
            if extent.last > first || extent.opaque_tail {
                self.extended.push(extent);
            }
            self.next = extent.last + 1;
        }
        let after = self.extended.partition_point(|span| span.first <= wanted);
        Some(
            self.extended[..after]
                .last()
                .copied()
                .filter(|span| span.last >= wanted)
                .unwrap_or_else(|| Extent::single(wanted)),
        )
    }
}

#[derive(Default)]
pub(crate) struct RecordIndex(Mutex<Partition>);

impl RecordIndex {
    #[cfg(test)]
    pub(crate) fn observe_trailer_lookup(&self, observer: impl Fn(usize) + Send + 'static) {
        self.0.lock().unwrap().trailer_observer = Some(Box::new(observer));
    }

    /// Copy the intersecting extents so a warm request never waits for a concurrent scan.
    pub(crate) fn cached_range(&self, range: LineRange, lines: &[Arc<Line>]) -> Option<Arc<Self>> {
        let start = range.start.index();
        let end = range.end.index().min(lines.len());
        let mut copy = Partition::default();
        if content_lines(lines) <= 1 {
            copy.next = lines.len();
        } else if start < end {
            let partition = match self.0.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            };
            if start < partition.start || end > partition.next {
                return None;
            }
            let before = partition
                .extended
                .partition_point(|record| record.last < start);
            let after = partition
                .extended
                .partition_point(|record| record.first < end);
            copy.extended = partition.extended[before..after].to_vec();
            copy.start = copy
                .extended
                .first()
                .map_or(start, |record| start.min(record.first));
            copy.next = copy
                .extended
                .last()
                .map_or(end, |record| end.max(record.last + 1));
        }
        Some(Arc::new(Self(Mutex::new(copy))))
    }

    pub(crate) fn edited(index: &mut Arc<Self>, first: usize) {
        if let Some(unique) = Arc::get_mut(index) {
            unique
                .0
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .invalidate_from(first);
        } else {
            // An in-flight request keeps the old partition with its old immutable lines.
            *index = Self::default().into();
        }
    }

    pub(crate) fn containing<'a>(
        &self,
        row: LineNo,
        lines: &'a [Arc<Line>],
        ctx: &Ctx,
        cancelled: &AtomicBool,
    ) -> Option<DocumentRecord<'a>> {
        lines.get(row.index())?;
        let cancelled = || cancelled.load(Ordering::Relaxed);
        let extent = loop {
            if cancelled() {
                return None;
            }
            let mut partition = match self.0.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    #[cfg(test)]
                    if let Some(signal) = tests::FIRST_WOULD_BLOCK.take() {
                        let _ = signal.send(());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
            };
            break partition.containing(row.index(), lines, ctx, &cancelled)?;
        };
        Some(DocumentRecord::new(extent, lines, ctx.line_bytes))
    }
}

pub(crate) struct DocumentRecord<'a> {
    pub first: LineNo,
    pub last: LineNo,
    pub bytes: Cow<'a, [u8]>,
    rows: &'a [Arc<Line>],
    skipped: Option<SkipReason>,
}

impl<'a> DocumentRecord<'a> {
    fn new(extent: Extent, lines: &'a [Arc<Line>], limit: u32) -> Self {
        let end = if extent.opaque_tail {
            extent.first
        } else {
            extent.last
        };
        let rows = &lines[extent.first..=end];
        let bytes = &rows[0].bytes;
        // Include the ambiguous physical break so the codec can reject the provisional split.
        let tail = if extent.opaque_tail {
            rows[0].ending()
        } else {
            &[]
        };
        let size = rows[..rows.len() - 1]
            .iter()
            .map(|line| line.bytes.len() + line.ending().len())
            .sum::<usize>()
            + rows.last().expect("record row").bytes.len()
            + tail.len();
        let skipped = (size > limit as usize).then_some(SkipReason::LineBytes(limit));
        let bytes = if (rows.len() == 1 && tail.is_empty()) || skipped.is_some() {
            Cow::Borrowed(bytes.as_ref())
        } else {
            let mut joined = Vec::with_capacity(size);
            for (index, line) in rows.iter().enumerate() {
                if index > 0 {
                    joined.extend_from_slice(rows[index - 1].ending());
                }
                joined.extend_from_slice(&line.bytes);
            }
            joined.extend_from_slice(tail);
            Cow::Owned(joined)
        };
        Self {
            first: LineNo::new(extent.first as u32),
            last: LineNo::new(extent.last as u32),
            bytes,
            rows,
            skipped,
        }
    }

    pub fn analysis_if_cached(&self) -> Option<Arc<LineAnalysis>> {
        if let Some(reason) = self.skipped {
            return Some(Arc::new(LineAnalysis::Skipped(reason)));
        }
        matches!(self.bytes, Cow::Borrowed(_))
            .then(|| self.rows[0].analysis_if_cached())
            .flatten()
    }

    pub fn locate(&self, offset: ByteOffset) -> (LineNo, ByteOffset) {
        locate(self.rows, self.first, offset)
    }
}

pub(crate) fn locate(
    rows: &[Arc<Line>],
    first: LineNo,
    offset: ByteOffset,
) -> (LineNo, ByteOffset) {
    let mut remaining = offset.index();
    for (index, row) in rows.iter().enumerate() {
        let length = row.bytes.len();
        let next = length + row.ending().len();
        if remaining < next || index + 1 == rows.len() {
            return (
                LineNo::new(first.raw() + index as u32),
                ByteOffset::from_len(remaining.min(length)).expect("source offset"),
            );
        }
        remaining -= next;
    }
    unreachable!("a record has a physical row")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::split_lines;

    thread_local! {
        pub(super) static FIRST_WOULD_BLOCK: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn cancellation_finishes_a_record_lookup_while_the_index_remains_busy() {
        let rows = split_lines(b"8=FIX.4.4|9=5|35=0|10=163|");
        let ctx = Ctx::for_test("FIX.4.4");
        let index = RecordIndex::default();
        let cancelled = AtomicBool::new(false);
        let guard = index.0.lock().unwrap();
        let (signal, contention) = std::sync::mpsc::channel();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                FIRST_WOULD_BLOCK.set(Some(signal));
                let record = index.containing(LineNo::new(0), &rows, &ctx, &cancelled);
                let _ = send.send(record.is_none());
            });
            let first_attempt = contention.recv_timeout(Duration::from_secs(2));
            cancelled.store(true, Ordering::Relaxed);
            let result = receive.recv_timeout(Duration::from_secs(2));
            drop(guard);
            assert_eq!(first_attempt, Ok(()));
            assert_eq!(result, Ok(true));
        });
    }

    #[test]
    fn a_busy_index_yields_immediately_and_single_row_documents_need_no_index() {
        let rows = split_lines(b"8=FIX.4.4|\n35=A|");
        let index = RecordIndex::default();
        let range = LineRange::new(LineNo::new(0), LineNo::new(1));
        let guard = index.0.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let busy = index.cached_range(range, &rows).is_none();
                let single = index.cached_range(range, &rows[..1]).is_some();
                let _ = send.send((busy, single));
            });
            let result = receive.recv_timeout(Duration::from_secs(2));
            drop(guard);
            assert_eq!(result, Ok((true, true)));
        });
    }

    #[test]
    fn a_cached_range_keeps_the_whole_overlapping_record_without_other_extents() {
        let frame = "8=FIX.4.4|9=21|35=A|95=7|96=abc\ndef|10=000|";
        let rows = split_lines(format!("{frame}\n{frame}\n{frame}").as_bytes());
        let ctx = Ctx::for_test("FIX.4.4");
        let index = RecordIndex::default();
        let range = |first, end| LineRange::new(LineNo::new(first), LineNo::new(end));
        let cancelled = AtomicBool::new(false);
        assert!(index.cached_range(range(3, 4), &rows).is_none());
        assert!(index
            .containing(LineNo::new(5), &rows, &ctx, &cancelled)
            .is_some());
        let copy = index.cached_range(range(3, 4), &rows).unwrap();
        assert_eq!(copy.0.lock().unwrap().extended.len(), 1);
        let row = copy
            .containing(LineNo::new(3), &rows, &ctx, &cancelled)
            .unwrap();
        assert_eq!((row.first.raw(), row.last.raw()), (2, 3));
        assert_eq!(&*row.bytes, frame.as_bytes());
        // Even a lookup outside the private copy must resolve real record bounds.
        let earlier = copy
            .containing(LineNo::new(1), &rows, &ctx, &cancelled)
            .unwrap();
        assert_eq!((earlier.first.raw(), earlier.last.raw()), (0, 1));
    }

    #[test]
    fn cancellation_during_trailer_lookahead_commits_no_partial_record() {
        let text = format!(
            "8=FIX.4.4|9=99999|35=A|95=99|96=A\n{}8=FIX.4.4|9=5|35=0|10=163|",
            "fragment\n".repeat(256)
        );
        let rows = split_lines(text.as_bytes());
        let ctx = Ctx::for_test("FIX.4.4");
        let mut partition = Partition::default();
        let checks = std::cell::Cell::new(0);
        assert!(partition
            .containing(0, &rows, &ctx, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 16
            })
            .is_none());
        assert_eq!(partition.next, 0);
        assert!(partition.extended.is_empty());
        assert!((1..rows.len()).contains(&partition.byte_starts.len()));
        let retried = partition.containing(1, &rows, &ctx, &|| false).unwrap();
        assert!(retried.opaque_tail);
        assert_eq!((retried.first, retried.last), (0, 256));
    }

    #[test]
    fn an_oversized_record_borrows_the_first_row_instead_of_joining_payload_bytes() {
        let rows = split_lines(b"8=FIX.4.4|9=21|35=A|95=7|96=abc\ndef|10=000|");
        let extent = Extent {
            first: 0,
            last: 1,
            opaque_tail: false,
        };
        let record = DocumentRecord::new(extent, &rows, 30);
        assert!(matches!(record.skipped, Some(SkipReason::LineBytes(30))));
        assert!(
            matches!(record.bytes, Cow::Borrowed(bytes) if std::ptr::eq(bytes, &*rows[0].bytes))
        );
    }
}
