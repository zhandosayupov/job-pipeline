//! `difflib.SequenceMatcher(None, a, b).ratio()`: whether a draft went out as it was written. The same rule must count
//! the same drafts as unedited, so the quirks are kept: in a text of 200 characters or more the common characters start
//! no match, they only lengthen one.

use std::collections::HashMap;

pub(super) fn ratio(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut places: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, c) in b.iter().enumerate() {
        places.entry(*c).or_default().push(j);
    }
    if b.len() >= 200 {
        places.retain(|_, at| at.len() <= b.len() / 100 + 1);
    }
    let (mut same, mut todo) = (0, vec![(0, a.len(), 0, b.len())]);
    while let Some((a0, a1, b0, b1)) = todo.pop() {
        let (i, j, n) = longest(&a, &b, &places, (a0, a1, b0, b1));
        if n == 0 {
            continue;
        }
        same += n;
        if a0 < i && b0 < j {
            todo.push((a0, i, b0, j));
        }
        if i + n < a1 && j + n < b1 {
            todo.push((i + n, a1, j + n, b1));
        }
    }
    2.0 * same as f64 / (a.len() + b.len()) as f64
}

/// The longest common block of `a[a0..a1]` and `b[b0..b1]`: its places and its length.
fn longest(
    a: &[char],
    b: &[char],
    places: &HashMap<char, Vec<usize>>,
    (a0, a1, b0, b1): (usize, usize, usize, usize),
) -> (usize, usize, usize) {
    let (mut i, mut j, mut n) = (a0, b0, 0);
    // the length of the match that ends at a place of b, for the character of a before this one
    let mut ends: HashMap<usize, usize> = HashMap::new();
    for (x, c) in a.iter().enumerate().take(a1).skip(a0) {
        let mut now = HashMap::new();
        for &y in places
            .get(c)
            .into_iter()
            .flatten()
            .filter(|y| (b0..b1).contains(*y))
        {
            let len = y.checked_sub(1).and_then(|y| ends.get(&y)).unwrap_or(&0) + 1;
            now.insert(y, len);
            if len > n {
                (i, j, n) = (x + 1 - len, y + 1 - len, len);
            }
        }
        ends = now;
    }
    while i > a0 && j > b0 && a[i - 1] == b[j - 1] {
        (i, j, n) = (i - 1, j - 1, n + 1);
    }
    while i + n < a1 && j + n < b1 && a[i + n] == b[j + n] {
        n += 1;
    }
    (i, j, n)
}
