//! The record of every syntax element read, for comparing a parse with
//! another reader's.

use core::fmt;

/// The array subscripts of a syntax element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Index {
    /// A scalar element.
    None,
    /// `name[i]`.
    One(usize),
    /// `name[i][j]`.
    Two(usize, usize),
}

/// One syntax element as it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element {
    /// The element's name in the specification's syntax tables.
    pub name: &'static str,
    /// Its subscripts.
    pub index: Index,
    /// The position of its first bit, counted from the first bit of its OBU.
    pub position: usize,
    /// The number of bits it took.
    pub width: usize,
    /// The last 64 of those bits.
    pub raw: u64,
    /// Its value after its descriptor's parsing process.
    pub value: i64,
}

impl fmt::Display for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.position, self.name)?;
        match self.index {
            Index::None => {}
            Index::One(i) => write!(f, "[{i}]")?,
            Index::Two(i, j) => write!(f, "[{i}][{j}]")?,
        }
        write!(f, " {} {} {}", self.width, self.raw, self.value)
    }
}
