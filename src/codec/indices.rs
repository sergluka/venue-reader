use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};

/// Position in one message's fields.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct MessageFieldIdx(u32);

impl MessageFieldIdx {
    pub fn new(index: usize) -> Option<Self> {
        u32::try_from(index).ok().map(Self)
    }

    pub(crate) fn from_index(index: usize) -> Self {
        Self::new(index).expect("message field count fits in u32")
    }

    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// A zero-based instance position stored with a bias to keep optional links in two bytes.
#[repr(transparent)]
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct GroupInstanceIdx(NonZeroU16);

impl GroupInstanceIdx {
    pub(crate) const CAPACITY: usize = u16::MAX as usize;

    pub fn new(index: usize) -> Option<Self> {
        let encoded = u16::try_from(index).ok()?.checked_add(1)?;
        NonZeroU16::new(encoded).map(Self)
    }

    pub fn index(self) -> usize {
        usize::from(self.0.get() - 1)
    }
}

impl fmt::Debug for GroupInstanceIdx {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("GroupInstanceIdx")
            .field(&self.index())
            .finish()
    }
}

/// One-based number within a repeating group.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct EntryOrdinal(NonZeroU32);

impl EntryOrdinal {
    pub fn new(entry: u32) -> Option<Self> {
        NonZeroU32::new(entry).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for EntryOrdinal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn positions_keep_their_units_and_layout() {
        assert_eq!(size_of::<MessageFieldIdx>(), 4);
        assert_eq!(size_of::<Option<GroupInstanceIdx>>(), 2);
        assert_eq!(size_of::<EntryOrdinal>(), 4);
        let last = u32::MAX as usize - 1;
        assert_eq!(MessageFieldIdx::new(last).unwrap().index(), last);
        if let Some(too_large) = (u32::MAX as usize).checked_add(1) {
            assert_eq!(MessageFieldIdx::new(too_large), None);
        }
        let first = GroupInstanceIdx::new(0).unwrap();
        assert_eq!(first.index(), 0);
        assert_eq!(format!("{first:?}"), "GroupInstanceIdx(0)");
        assert!(first < GroupInstanceIdx::new(1).unwrap());
        assert_eq!(GroupInstanceIdx::new(usize::MAX), None);
    }

    #[test]
    fn entry_numbers_start_at_one() {
        assert_eq!(EntryOrdinal::new(0), None);
        for number in [1, 65_535] {
            let ordinal = EntryOrdinal::new(number).unwrap();
            assert_eq!(ordinal.get(), number);
            assert_eq!(ordinal.to_string(), number.to_string());
        }
    }
}
