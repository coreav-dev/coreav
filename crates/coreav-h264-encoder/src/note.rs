//! Throwaway counters: work of inter prediction that repeats within a macroblock.
use std::{cell::RefCell, collections::BTreeMap, panic::Location, sync::Mutex};

type Row = [u64; 8];
static TABLE: Mutex<BTreeMap<(&'static str, String, u32), Row>> = Mutex::new(BTreeMap::new());

#[derive(Clone, PartialEq)]
pub(crate) struct Block {
    pub(crate) picture: usize,
    pub(crate) component: usize,
    pub(crate) mv: (i32, i32),
    pub(crate) at: [usize; 4],
}

#[derive(Default)]
struct Seen {
    blocks: Vec<Block>,
    keys: Vec<(&'static str, Vec<i32>)>,
}
thread_local! { static SEEN: RefCell<Seen> = RefCell::default(); }

#[track_caller]
pub(crate) fn clear() {
    SEEN.with(|s| *s.borrow_mut() = Seen::default());
    add("macroblock", Location::caller(), [1, 0, 0, 0, 0, 0, 0, 0]);
}

fn add(kind: &'static str, at: &Location<'_>, row: Row) {
    let file = at.file().rsplit('/').next().unwrap_or("").to_string();
    let mut table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let held = table.entry((kind, file, at.line())).or_default();
    for (held, value) in held.iter_mut().zip(row) {
        *held += value;
    }
}

/// calls, samples, exact repeats, their samples, covered repeats, their samples, samples at positions held by one plane, repeats among those
pub(crate) fn block(b: Block, at: &Location<'_>) {
    let area = (b.at[2] * b.at[3]) as u64;
    let (exact, covered) = SEEN.with(|s| {
        let mut s = s.borrow_mut();
        let exact = s.blocks.contains(&b);
        let covered = s.blocks.iter().any(|o| {
            (o.picture, o.component, o.mv) == (b.picture, b.component, b.mv)
                && o.at[0] <= b.at[0]
                && o.at[1] <= b.at[1]
                && o.at[0] + o.at[2] >= b.at[0] + b.at[2]
                && o.at[1] + o.at[3] >= b.at[1] + b.at[3]
        });
        if !exact {
            s.blocks.push(b.clone());
        }
        (u64::from(exact), u64::from(covered))
    });
    let one = u64::from(b.component == 0 && b.mv.0 & 1 == 0 && b.mv.1 & 1 == 0);
    let kind = if b.component == 0 { "luma" } else { "chroma" };
    add(kind, at, [1, area, exact, exact * area, covered, covered * area, one * area, one * covered * area]);
}

/// calls, repeats
pub(crate) fn key(kind: &'static str, key: Vec<i32>, at: &Location<'_>) {
    let again = SEEN.with(|s| {
        let mut s = s.borrow_mut();
        let again = s.keys.contains(&(kind, key.clone()));
        if !again {
            s.keys.push((kind, key));
        }
        u64::from(again)
    });
    add(kind, at, [1, again, 0, 0, 0, 0, 0, 0]);
}

pub(crate) fn size(kind: &'static str, bytes: usize) {
    let mut table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    table.insert(("size", kind.to_string(), 0), [bytes as u64, 0, 0, 0, 0, 0, 0, 0]);
}

pub(crate) fn print() {
    let Ok(path) = std::env::var("NOTE_OUT") else { return };
    let table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let text: String = table.iter().map(|((k, f, l), r)| format!("{k} {f}:{l} {r:?}\n")).collect();
    let _ = std::fs::write(path, text);
}
