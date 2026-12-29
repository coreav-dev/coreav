use super::*;

#[test]
fn only_samples_made_final_are_read_and_only_the_others_written() {
    let mut writer = SampleWriter::<u8>::new(6).unwrap();
    let shared = writer.shared();
    assert_eq!((shared.len(), shared.is_empty()), (6, false));
    assert!(shared.done().is_empty());
    writer.open().copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    writer.finish(2);
    assert_eq!((shared.done(), writer.first_open()), (&[1, 2][..], 2));
    writer.open().fill(9);
    assert_eq!(writer.all(), [1, 2, 9, 9, 9, 9]);
    writer.finish(1);
    assert_eq!(shared.done(), [1, 2]);
    writer.finish(7);
    assert_eq!(shared.done(), [1, 2, 9, 9, 9, 9]);
    assert!(writer.open().is_empty());
}

#[test]
fn samples_are_written_again_only_once_nothing_else_holds_them() {
    let mut writer = SampleWriter::<u16>::new(3).unwrap();
    writer.open().fill(700);
    writer.finish(3);
    let (kept, given) = (writer.shared(), writer.shared());
    drop(writer);
    assert!(SampleWriter::again(given).is_none());
    assert_eq!(kept.done(), [700; 3]);
    let mut again = SampleWriter::again(kept).unwrap();
    assert_eq!((again.first_open(), again.all()), (0, &[700; 3][..]));
    again.open().fill(1);
    assert_eq!(again.shared().done(), []);
}

#[test]
fn a_slice_of_final_samples_stays_as_later_ones_are_written() {
    let mut writer = SampleWriter::<u8>::new(4).unwrap();
    let shared = writer.shared();
    writer.open().fill(1);
    writer.finish(2);
    let done = shared.done();
    writer.open().fill(2);
    assert_eq!(done, [1, 1]);
    writer.finish(4);
    assert_eq!((done, shared.done()), (&[1, 1][..], &[1, 1, 2, 2][..]));
}

#[test]
fn threads_read_final_samples_while_later_ones_are_written() {
    let len = if cfg!(miri) { 64 } else { 4096 };
    let mut writer = SampleWriter::<u16>::new(len).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let shared = writer.shared();
            scope.spawn(move || {
                let mut seen = 0;
                while seen < len {
                    let done = shared.done();
                    assert!(done.len() >= seen);
                    assert!(done.iter().zip(0..).all(|(s, i)| *s == i));
                    seen = done.len();
                    std::thread::yield_now();
                }
            });
        }
        for end in (8..=len).step_by(8) {
            for (sample, value) in writer.open().iter_mut().take(8).zip(end as u16 - 8..) {
                *sample = value;
            }
            writer.finish(end);
        }
    });
}

#[test]
fn no_samples_and_too_many_are_no_panic() {
    let mut none = SampleWriter::<u8>::new(0).unwrap();
    none.finish(1);
    assert!(none.open().is_empty() && none.shared().is_empty() && none.shared().done().is_empty());
    assert!(SampleWriter::<u16>::new(usize::MAX).is_err());
}
