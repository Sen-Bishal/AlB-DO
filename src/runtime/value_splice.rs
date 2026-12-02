//! What changed between two JSON arrays, as one splice.
//!
//! A React island holds its live value as data, not as rows of markup. Sending
//! it the whole value on every write costs the size of the view; nearly every
//! write changes one run of rows. This finds that run by position — the rows
//! before it and the rows after it are the same bytes — so it needs no key, and
//! an append, an edit, a removal and an insert anywhere are the same shape.
//!
//! Rows are compared as the bytes they are stored as. Two spellings of one value
//! compare as different, which costs a row and is never wrong.

use std::ops::Range;

/// Replace `removed` rows at `at` with `rows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Splice {
    pub at: usize,
    pub removed: usize,
    /// Each inserted row's JSON.
    pub rows: Vec<Vec<u8>>,
}

impl Splice {
    /// The inserted rows' total size.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.rows
            .iter()
            .fold(0usize, |sum, row| sum.saturating_add(row.len()))
    }
}

/// The splice that turns `previous` into `next`, when both are arrays.
#[must_use]
pub fn splice(previous: &[u8], next: &[u8]) -> Option<Splice> {
    let before = elements(previous)?;
    let after = elements(next)?;
    let was = |index: usize| before.get(index).and_then(|at| previous.get(at.clone()));
    let is = |index: usize| after.get(index).and_then(|at| next.get(at.clone()));

    let shortest = before.len().min(after.len());
    let mut head = 0usize;
    while head < shortest && was(head) == is(head) {
        head = head.saturating_add(1);
    }
    let mut tail = 0usize;
    while tail < shortest.saturating_sub(head)
        && was(before.len().saturating_sub(tail).saturating_sub(1))
            == is(after.len().saturating_sub(tail).saturating_sub(1))
    {
        tail = tail.saturating_add(1);
    }
    let rows = after
        .get(head..after.len().saturating_sub(tail))?
        .iter()
        .filter_map(|at| next.get(at.clone()).map(<[u8]>::to_vec))
        .collect();
    Some(Splice {
        at: head,
        removed: before.len().saturating_sub(tail).saturating_sub(head),
        rows,
    })
}

/// Where each element of a JSON array is. `None` for anything else.
fn elements(json: &[u8]) -> Option<Vec<Range<usize>>> {
    let blank = |byte: &u8| byte.is_ascii_whitespace();
    let open = json.iter().position(|byte| !blank(byte))?;
    if json.get(open) != Some(&b'[') {
        return None;
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut start = open.checked_add(1)?;
    let push = |out: &mut Vec<Range<usize>>, start: usize, end: usize| -> Option<()> {
        let text = json.get(start..end)?;
        let lead = text.iter().take_while(|byte| blank(byte)).count();
        let trail = text.iter().rev().take_while(|byte| blank(byte)).count();
        if lead < text.len() {
            out.push(start.checked_add(lead)?..end.checked_sub(trail)?);
            Some(())
        } else {
            None
        }
    };
    for (at, byte) in json.iter().enumerate().skip(start) {
        if quoted {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'[' | b'{' => depth = depth.checked_add(1)?,
            b']' if depth == 0 => {
                let last = push(&mut out, start, at);
                // `[1,]` is not an array; `[]` is.
                if last.is_none() && !out.is_empty() {
                    return None;
                }
                let rest = json.get(at.checked_add(1)?..)?;
                return rest.iter().all(blank).then_some(out);
            }
            b']' | b'}' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => {
                push(&mut out, start, at)?;
                start = at.checked_add(1)?;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn of(previous: &str, next: &str) -> Option<(usize, usize, Vec<String>)> {
        splice(previous.as_bytes(), next.as_bytes()).map(|one| {
            (
                one.at,
                one.removed,
                one.rows
                    .iter()
                    .map(|row| String::from_utf8_lossy(row).to_string())
                    .collect(),
            )
        })
    }

    #[test]
    fn every_single_change_is_the_rows_it_changed() {
        let rows = |list: &[&str]| {
            list.iter()
                .map(|row| (*row).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(of("[]", "[1]"), Some((0, 0, rows(&["1"]))));
        assert_eq!(of("[1,2]", "[1,2,3]"), Some((2, 0, rows(&["3"]))));
        assert_eq!(of("[1,2]", "[0,1,2]"), Some((0, 0, rows(&["0"]))));
        assert_eq!(of("[1,2,3]", "[1,9,3]"), Some((1, 1, rows(&["9"]))));
        assert_eq!(of("[1,2,3]", "[1,3]"), Some((1, 1, rows(&[]))));
        assert_eq!(of("[1,2,3]", "[]"), Some((0, 3, rows(&[]))));
        assert_eq!(of("[1,2]", "[1,2]"), Some((2, 0, rows(&[]))));
        assert_eq!(of("[1,1,1]", "[1,1]"), Some((2, 1, rows(&[]))));
    }

    #[test]
    fn what_is_inside_a_row_does_not_end_it() {
        let row = r#"{"a":"],[{\"\\","b":[1,{"c":[]}]}"#;
        assert_eq!(
            of(&format!("[{row}]"), &format!(" [ {row} , {row} ] \n")),
            Some((1, 0, vec![row.to_string()]))
        );
    }

    #[test]
    fn anything_that_is_not_two_arrays_is_sent_whole() {
        for (previous, next) in [
            ("", "[1]"),
            ("null", "[1]"),
            ("[1]", "{}"),
            ("[1", "[1]"),
            ("[1]", "[1]x"),
            ("[1,]", "[1]"),
            ("[1}]", "[1]"),
            ("\"[\"", "[1]"),
        ] {
            assert_eq!(of(previous, next), None, "{previous} {next}");
        }
    }

    /// Applying the splice gives `next`, whatever the two are.
    #[test]
    fn applying_it_gives_the_next_value() {
        let mut seed = 7u32;
        let mut draw = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        for _ in 0..2_000 {
            let mut list = |len: u32| -> Vec<u32> { (0..len).map(|_| draw(4)).collect() };
            let (previous, next) = (list(6), list(6));
            let (previous, next) = (
                previous
                    .get(..previous.len() - (previous.len() % 3))
                    .unwrap()
                    .to_vec(),
                next,
            );
            let text = |list: &Vec<u32>| serde_json::to_vec(list).unwrap();
            let one = splice(&text(&previous), &text(&next)).unwrap();
            let mut applied = previous.clone();
            let rows: Vec<u32> = one
                .rows
                .iter()
                .map(|row| serde_json::from_slice(row).unwrap())
                .collect();
            applied.splice(one.at..one.at + one.removed, rows);
            assert_eq!(applied, next);
        }
    }
}
