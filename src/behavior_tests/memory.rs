//! What is left of a passphrase in the memory of netui.
//!
//! This looks at all of it, as a core dump would. Only the part of netui is tested. The copies
//! that zbus and crossterm make are listed in `AUDIT.md` under S5.

use std::{fs, fs::File, os::unix::fs::FileExt};

use crossterm::event::KeyCode;
use tokio::{runtime::Builder, sync::mpsc};
use zeroize::Zeroizing;

use super::{Harness, known, secured};
use crate::{actions::Actions, backend::bus::Bus, event::BackendEvent};

/// Longer than what the field has room for at first, so that it has to grow.
const LENGTH: usize = 200;
const FRAGMENT: usize = 16;
/// Where the fragments begin that are looked for. Not at 0, because the allocator writes its own
/// data over the first bytes of what is freed.
const FRAGMENTS: [usize; 4] = [16, 40, 100, LENGTH - FRAGMENT];

/// The passphrase, one letter at a time. The test must not hold the text itself, or it would find
/// that.
fn letter(position: usize) -> u8 {
    b'a' + ((position * position * 7 + position * 3 + 5) % 26) as u8
}

fn has_fragment(memory: &[u8]) -> bool {
    memory.windows(FRAGMENT).any(|window| {
        FRAGMENTS.iter().any(|start| {
            window
                .iter()
                .enumerate()
                .all(|(offset, byte)| *byte == letter(start + offset))
        })
    })
}

/// Whether any memory that netui can write to holds a part of the passphrase.
fn passphrase_is_in_memory() -> bool {
    let maps = fs::read_to_string("/proc/self/maps").expect("the list of mappings");
    let memory = File::open("/proc/self/mem").expect("the memory");
    // Wiped, or the next search would find what this one has read.
    let mut chunk = Zeroizing::new(vec![0; 1 << 16]);

    for line in maps.lines() {
        let mut columns = line.split_ascii_whitespace();
        let (Some(range), Some(access)) = (columns.next(), columns.next()) else {
            continue;
        };
        if !access.starts_with("rw") {
            continue;
        }
        let (start, end) = range.split_once('-').expect("a range");
        let address = |text| u64::from_str_radix(text, 16).expect("an address");
        let (mut start, end) = (address(start), address(end));
        while start < end {
            let length = chunk.len().min((end - start) as usize);
            // The other tests go on meanwhile, so a mapping can be gone.
            if memory.read_exact_at(&mut chunk[..length], start).is_err() {
                break;
            }
            if has_fragment(&chunk[..length]) {
                return true;
            }
            if start + length as u64 == end {
                break;
            }
            // A fragment can lie across the border of two chunks.
            start += (length - FRAGMENT) as u64;
        }
    }
    false
}

/// One test for all of it. Two at a time would find the passphrase of each other.
#[test]
fn a_passphrase_is_gone_from_memory_after_its_prompt() {
    let type_passphrase = || {
        let mut harness = Harness::with_networks(vec![secured("home", 80)]);
        harness.press(KeyCode::Enter);
        for position in 0..LENGTH {
            harness.press(KeyCode::Char(letter(position).into()));
        }
        harness
    };
    assert!(!passphrase_is_in_memory(), "before it was typed");

    let mut canceled = type_passphrase();
    assert!(passphrase_is_in_memory(), "the search does not work");
    canceled.press(KeyCode::Esc);
    assert!(!passphrase_is_in_memory(), "after Esc");

    let mut deleted = type_passphrase();
    for _ in 0..LENGTH {
        deleted.press(KeyCode::Backspace);
    }
    deleted.press(KeyCode::Enter);
    drop(deleted);
    assert!(!passphrase_is_in_memory(), "after deleting it");

    let mut submitted = type_passphrase();
    submitted.press(KeyCode::Enter);
    let connect = submitted.effects.pop().expect("a connection");
    assert!(passphrase_is_in_memory(), "the connection needs it");
    // It only runs inside `block_on`, and so never reaches the system bus.
    let runtime = Builder::new_current_thread().build().expect("a runtime");
    let (events, _events) = mpsc::channel(1);
    let mut actions = Actions::new(Bus::default(), events);
    let guard = runtime.enter();
    assert_eq!(actions.run(connect), None);
    drop(guard);
    assert_eq!(runtime.metrics().num_alive_tasks(), 1);
    assert!(passphrase_is_in_memory(), "its task needs it");
    // Drops the task.
    drop((runtime, submitted));
    assert!(!passphrase_is_in_memory(), "after the connection");

    // The same if the running action asks for it.
    let answer_question = || {
        let mut harness = Harness::with_networks(vec![known("home", 80)]);
        harness.press(KeyCode::Enter);
        let (answer, answers) = mpsc::channel(1);
        harness.apply(BackendEvent::AskPassword {
            network: known("home", 80),
            answer,
        });
        for position in 0..LENGTH {
            harness.press(KeyCode::Char(letter(position).into()));
        }
        (harness, answers)
    };
    let (mut canceled, _answers) = answer_question();
    assert!(passphrase_is_in_memory(), "it was not typed");
    canceled.press(KeyCode::Esc);
    assert!(!passphrase_is_in_memory(), "after Esc in a question");

    let (mut late, _answers) = answer_question();
    late.apply(BackendEvent::ActionProgress("the time is over".into()));
    assert!(!passphrase_is_in_memory(), "after the time limit");

    let (mut answered, answers) = answer_question();
    answered.press(KeyCode::Enter);
    assert!(passphrase_is_in_memory(), "iwd needs it");
    // The action has ended without taking it.
    drop(answers);
    assert!(!passphrase_is_in_memory(), "after an answer that was late");
}
