//! Bounded batches of original rows and their source-order selection bits.
use crate::ir::{CmpOp, EvalError};
use std::borrow::Borrow;

pub(super) const WIDTH: usize = u64::BITS as usize;

pub enum Rows<'a, T> {
    Values(&'a [T]),
    Refs(&'a [&'a T]),
}
pub(super) struct Prefix<'a, T>(pub(super) Rows<'a, T>);

/// A native comparison can return either the matching positions or the rejected prefix.
pub(super) trait MatchRows<T>: Sized {
    type Output;
    fn matching(self, test: impl Fn(&T) -> bool) -> Self::Output;

    #[inline]
    fn compare<N: Copy + Ord>(self, op: CmpOp, rhs: N, read: impl Fn(&T) -> N) -> Self::Output {
        self.compare_by(op, read, |_| rhs)
    }

    #[inline]
    fn compare_by<N: Ord>(
        self,
        op: CmpOp,
        left: impl Fn(&T) -> N,
        right: impl Fn(&T) -> N,
    ) -> Self::Output {
        match op {
            CmpOp::Eq => self.matching(|r| left(r) == right(r)),
            CmpOp::Ne => self.matching(|r| left(r) != right(r)),
            CmpOp::Lt => self.matching(|r| left(r) < right(r)),
            CmpOp::Le => self.matching(|r| left(r) <= right(r)),
            CmpOp::Gt => self.matching(|r| left(r) > right(r)),
            CmpOp::Ge => self.matching(|r| left(r) >= right(r)),
        }
    }
}

impl<T> MatchRows<T> for Rows<'_, T> {
    type Output = u64;
    #[inline]
    fn matching(self, test: impl Fn(&T) -> bool) -> u64 {
        self.mask(test)
    }
}

impl<T> MatchRows<T> for Prefix<'_, T> {
    type Output = usize;
    #[inline]
    fn matching(self, test: impl Fn(&T) -> bool) -> usize {
        self.0.rejected_prefix(test)
    }
}

impl<T> Copy for Rows<'_, T> {}
impl<T> Clone for Rows<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, T> Rows<'a, T> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Values(s) => s.len(),
            Self::Refs(s) => s.len(),
        }
    }
    pub(super) fn slice(self, start: usize, end: usize) -> Self {
        match self {
            Self::Values(s) => Self::Values(&s[start..end]),
            Self::Refs(s) => Self::Refs(&s[start..end]),
        }
    }

    #[inline]
    pub fn mask(self, test: impl Fn(&T) -> bool) -> u64 {
        #[inline]
        fn bits<T>(rows: &[T], test: impl Fn(&T) -> bool) -> u64 {
            // The fixed eight-row loop gives LLVM constant bit positions for the hot path.
            let mut chunks = rows.chunks_exact(8);
            let mut mask = 0;
            for (i, chunk) in chunks.by_ref().enumerate() {
                let chunk: &[T; 8] = chunk.try_into().unwrap();
                let byte = chunk
                    .iter()
                    .rev()
                    .fold(0u8, |n, r| (n << 1) | u8::from(test(r)));
                mask |= u64::from(byte) << (8 * i);
            }
            let tail = chunks.remainder();
            if !tail.is_empty() {
                let byte = tail
                    .iter()
                    .rev()
                    .fold(0u8, |n, r| (n << 1) | u8::from(test(r)));
                mask |= u64::from(byte) << (rows.len() - tail.len());
            }
            mask
        }
        match self {
            Self::Values(s) => bits(s, test),
            Self::Refs(s) => bits(s, |r| test(*r)),
        }
    }

    #[inline]
    pub fn compare<N: Copy + Ord>(self, op: CmpOp, rhs: N, read: impl Fn(&T) -> N) -> u64 {
        MatchRows::compare(self, op, rhs, read)
    }

    /// Length of the prefix rejected by a native predicate. A fixed-size group lets
    /// the compiler unroll the search while retaining source-order short-circuiting.
    #[inline]
    pub(super) fn rejected_prefix(self, test: impl Fn(&T) -> bool) -> usize {
        #[inline]
        fn prefix<I>(rows: &[I], test: impl Fn(&I) -> bool) -> usize {
            const GROUP: usize = 16;
            let Some((first, rest)) = rows.split_first() else {
                return 0;
            };
            if test(first) {
                return 0;
            }
            let mut groups = rest.chunks_exact(GROUP);
            for (i, group) in groups.by_ref().enumerate() {
                let group: &[I; GROUP] = group.try_into().unwrap();
                if let Some(j) = group.iter().position(&test) {
                    return 1 + i * GROUP + j;
                }
            }
            let tail = groups.remainder();
            rows.len() - tail.len() + tail.iter().position(test).unwrap_or(tail.len())
        }
        match self {
            Self::Values(s) => prefix(s, test),
            Self::Refs(s) => prefix(s, |r| test(r)),
        }
    }

    pub(super) fn checked_mask(
        self,
        mut active: u64,
        mut test: impl FnMut(&T) -> Result<bool, EvalError>,
    ) -> Result<u64, EvalError> {
        let mut matched = 0;
        while active != 0 {
            let i = active.trailing_zeros() as usize;
            let row = match self {
                Self::Values(s) => &s[i],
                Self::Refs(s) => s[i],
            };
            if test(row)? {
                matched |= 1 << i;
            }
            active &= active - 1;
        }
        Ok(matched)
    }

    /// Each block holds at most 64 lanes. Their 64-bit values always fit
    /// in the corresponding 128-bit accumulator. Only primitive columns use
    /// this path, so dense blocks can zero rejected lanes before widening.
    #[inline]
    pub(crate) fn integer_sum<N>(self, mask: u64, read: impl Fn(&T, bool) -> N) -> N
    where
        N: Default + std::ops::AddAssign,
    {
        let mut total = N::default();
        if mask.count_ones() as usize * 4 < self.len() {
            self.visit(mask, |row| {
                total += read(row, true);
                Ok(())
            })
            .expect("infallible integer read");
            return total;
        }
        #[inline]
        fn dense<I, N: Default + std::ops::AddAssign>(
            rows: &[I],
            mut mask: u64,
            read: impl Fn(&I, bool) -> N,
        ) -> N {
            let mut total = N::default();
            for row in rows {
                total += read(row, mask & 1 != 0);
                mask >>= 1;
            }
            total
        }
        match self {
            Self::Values(s) => dense(s, mask, read),
            Self::Refs(s) => dense(s, mask, |row, keep| read(row, keep)),
        }
    }

    #[inline]
    pub(crate) fn visit(
        self,
        mask: u64,
        mut f: impl FnMut(&T) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        #[inline]
        fn selected<I>(
            items: &[I],
            mut mask: u64,
            mut visit: impl FnMut(&I) -> Result<(), EvalError>,
        ) -> Result<(), EvalError> {
            if mask == low_bits(items.len()) {
                return items.iter().try_for_each(visit);
            }
            while mask != 0 {
                let index = mask.trailing_zeros() as usize;
                visit(&items[index])?;
                mask &= mask - 1;
            }
            Ok(())
        }
        match self {
            Self::Values(s) => selected(s, mask, f),
            Self::Refs(s) => selected(s, mask, |r| f(*r)),
        }
    }
}

#[inline]
pub(super) fn low_bits(n: usize) -> u64 {
    if n == WIDTH {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

pub(super) fn borrowed<I: Borrow<T>, T, R>(items: &[I], f: impl FnOnce(Rows<'_, T>) -> R) -> R {
    let first = items[0].borrow();
    let mut refs = [first; WIDTH];
    for (dst, item) in refs.iter_mut().zip(items) {
        *dst = item.borrow();
    }
    f(Rows::Refs(&refs[..items.len()]))
}

pub(super) fn drop_first(mut mask: u64, n: usize) -> u64 {
    if n == mask.count_ones() as usize {
        return 0;
    }
    for _ in 0..n {
        mask &= mask - 1;
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn seeking_consumes_only_through_the_first_match() {
        let values: Vec<_> = (0..400).collect();
        let refs: Vec<_> = values.iter().collect();
        for rows in [Rows::Values(&values), Rows::Refs(&refs)] {
            for target in [0, 1, 7, 8, 63, 64, 65, 255, 399, 400] {
                let reads = Cell::new(0);
                let skipped = rows.rejected_prefix(|row| {
                    reads.set(reads.get() + 1);
                    *row == target
                });
                assert_eq!(skipped, target);
                assert_eq!(reads.get(), (target + 1).min(values.len()));
            }
        }
    }

    #[test]
    fn each_lane_is_tested_once_including_empty_blocks_and_the_top_bit() {
        let values: Vec<_> = (0..WIDTH).collect();
        let refs: Vec<_> = values.iter().collect();
        for length in [0, 1, 7, 8, 9, 63, 64] {
            for rows in [Rows::Values(&values[..length]), Rows::Refs(&refs[..length])] {
                for first in 0..=WIDTH {
                    let reads = Cell::new(0);
                    let mask = rows.mask(|r| {
                        reads.set(reads.get() + 1);
                        *r >= first && (*r - first) % 3 == 0
                    });
                    let expected = (0..length)
                        .filter(|i| *i >= first && (*i - first) % 3 == 0)
                        .fold(0, |m, i| m | (1u64 << i));
                    assert_eq!(mask, expected);
                    assert_eq!(reads.get(), length);
                }
            }
        }
    }
}
