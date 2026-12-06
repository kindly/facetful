//! The one sort of the wasm build. std's slice sorts are fast, and each
//! element type and comparator is its own copy of the algorithm: 61
//! functions, 71 KB of the shipped wasm (8.6%, measured 2026-12-06). Here
//! one routine sorts `u32`s through a `dyn` comparator, and every other
//! sort is a sort of indices into its slice followed by a gather.
//!
//! The shared routine is a merge sort: stable, and the fewest compares of
//! the simple sorts, which is what counts when each one is a `dyn` call into
//! a text or key-tuple compare. The inlined copies ([`sort_copy_by`]) are a
//! three-way quicksort, so runs of equal keys (capacities, years) cost one
//! pass; insertion sort for short ranges; heapsort when the recursion goes
//! deeper than a balanced one would, so the worst case stays n log n.

use core::cmp::Ordering::{self, Greater, Less};

/// Stable sort of `v` under `cmp`: the shared copy, a `dyn` call per compare.
pub fn sort_u32_by(v: &mut [u32], cmp: &mut dyn FnMut(u32, u32) -> Ordering) {
    let mut buf = vec![0u32; v.len() / 2 + 1];
    merge_sort(v, &mut buf, cmp);
}

fn merge_sort(v: &mut [u32], buf: &mut [u32], cmp: &mut dyn FnMut(u32, u32) -> Ordering) {
    let n = v.len();
    if n <= 16 {
        for i in 1..n {
            let x = v[i];
            let mut j = i;
            while j > 0 && cmp(v[j - 1], x) == Greater {
                v[j] = v[j - 1];
                j -= 1;
            }
            v[j] = x;
        }
        return;
    }
    let mid = n / 2;
    merge_sort(&mut v[..mid], buf, cmp);
    merge_sort(&mut v[mid..], buf, cmp);
    // already in order (sorted input, or a lucky split): nothing to merge
    if cmp(v[mid - 1], v[mid]) != Greater {
        return;
    }
    let left = &mut buf[..mid];
    left.copy_from_slice(&v[..mid]);
    let (mut i, mut j, mut k) = (0, mid, 0);
    while i < mid && j < n {
        // the right one only when strictly smaller: ties keep their order
        if cmp(v[j], left[i]) == Less {
            v[k] = v[j];
            j += 1;
        } else {
            v[k] = left[i];
            i += 1;
        }
        k += 1;
    }
    v[k..k + mid - i].copy_from_slice(&left[i..]);
}

/// Ascending. Its own copy of the algorithm with the compare inlined: the
/// word index sorts many short id lists (a `dyn` compare measured +37% on
/// the index build).
pub fn sort_u32(v: &mut [u32]) {
    sort_copy_by(v, |a, b| a.cmp(b));
}

/// Unstable sort with the compare inlined, moving the elements themselves:
/// each caller is another copy of the algorithm (about 1 KB), so this is for
/// the sorts a query waits on, not for convenience.
pub fn sort_copy_by<T: Copy>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    let limit = 2 * (usize::BITS - v.len().leading_zeros()) + 8;
    quick(v, &mut cmp, limit);
}

/// Stable sort of any slice: its indices are sorted, then the elements
/// gathered.
#[cfg_attr(feature = "small", optimize(size))]
pub fn sort_by<T>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    if v.len() < 2 {
        return;
    }
    let mut perm: Vec<u32> = (0..v.len() as u32).collect();
    sort_u32_by(&mut perm, &mut |a, b| cmp(&v[a as usize], &v[b as usize]));
    gather(v, &mut perm);
}

/// Ascending, for element types other than `u32` (which has [`sort_u32`]).
#[cfg_attr(feature = "small", optimize(size))]
pub fn sort<T: Ord>(v: &mut [T]) {
    sort_by(v, T::cmp);
}

/// `v[i] = old v[perm[i]]`, for `perm` a permutation of `0..v.len()`: in
/// place, one cycle at a time. A slot's top bit in `perm` marks it done.
#[cfg_attr(feature = "small", optimize(size))]
fn gather<T>(v: &mut [T], perm: &mut [u32]) {
    const DONE: u32 = 1 << 31;
    assert!(perm.len() == v.len() && v.len() < DONE as usize);
    for i in 0..v.len() {
        if perm[i] & DONE != 0 {
            continue;
        }
        // the element that started at `i` rides along the cycle: each swap
        // drops the right element into `j` and carries it to the next slot
        let mut j = i;
        loop {
            let src = perm[j] as usize;
            perm[j] |= DONE;
            if src == i {
                break;
            }
            v.swap(j, src);
            j = src;
        }
    }
}

fn quick<T: Copy, F: FnMut(&T, &T) -> Ordering>(mut v: &mut [T], cmp: &mut F, mut limit: u32) {
    loop {
        let n = v.len();
        if n <= 20 {
            insertion(v, cmp);
            return;
        }
        if limit == 0 {
            heap(v, cmp);
            return;
        }
        limit -= 1;
        let p = if n < 128 {
            med3(v[0], v[n / 2], v[n - 1], cmp)
        } else {
            let s = n / 8;
            let a = med3(v[0], v[s], v[2 * s], cmp);
            let b = med3(v[3 * s], v[4 * s], v[5 * s], cmp);
            let c = med3(v[6 * s], v[7 * s], v[n - 1], cmp);
            med3(a, b, c, cmp)
        };
        // Two passes, each a swap per element and no branch on the compare
        // (random keys mispredict half the time): first [0, lt) below the
        // pivot, then [lt, gt) equal to it, leaving [gt, n) above. The pivot
        // is one of the elements, so the equal run is never empty.
        let mut lt = 0;
        for i in 0..n {
            let below = cmp(&v[i], &p) == Less;
            v.swap(i, lt);
            lt += below as usize;
        }
        let mut gt = lt;
        for i in lt..n {
            let equal = cmp(&p, &v[i]) != Less;
            v.swap(i, gt);
            gt += equal as usize;
        }
        let (left, rest) = v.split_at_mut(lt);
        let right = &mut rest[gt - lt..];
        // recurse into the shorter side, loop on the longer: log n stack
        if left.len() < right.len() {
            quick(left, cmp, limit);
            v = right;
        } else {
            quick(right, cmp, limit);
            v = left;
        }
    }
}

fn med3<T: Copy, F: FnMut(&T, &T) -> Ordering>(a: T, b: T, c: T, cmp: &mut F) -> T {
    if cmp(&a, &b) == Less {
        if cmp(&b, &c) == Less {
            b
        } else if cmp(&a, &c) == Less {
            c
        } else {
            a
        }
    } else if cmp(&a, &c) == Less {
        a
    } else if cmp(&b, &c) == Less {
        c
    } else {
        b
    }
}

fn insertion<T: Copy, F: FnMut(&T, &T) -> Ordering>(v: &mut [T], cmp: &mut F) {
    for i in 1..v.len() {
        let x = v[i];
        let mut j = i;
        while j > 0 && cmp(&v[j - 1], &x) == Greater {
            v[j] = v[j - 1];
            j -= 1;
        }
        v[j] = x;
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn heap<T: Copy, F: FnMut(&T, &T) -> Ordering>(v: &mut [T], cmp: &mut F) {
    let n = v.len();
    let mut sift = |v: &mut [T], mut i: usize, n: usize| loop {
        let mut c = 2 * i + 1;
        if c >= n {
            break;
        }
        if c + 1 < n && cmp(&v[c], &v[c + 1]) == Less {
            c += 1;
        }
        if cmp(&v[i], &v[c]) != Less {
            break;
        }
        v.swap(i, c);
        i = c;
    };
    for i in (0..n / 2).rev() {
        sift(v, i, n);
    }
    for end in (1..n).rev() {
        v.swap(0, end);
        sift(v, 0, end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn agrees_with_std_on_many_shapes() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        for n in [0, 1, 2, 3, 19, 20, 21, 127, 128, 129, 1000, 50_000] {
            for shape in 0..7 {
                let v: Vec<u32> = (0..n as u32)
                    .map(|i| match shape {
                        0 => rng(&mut seed) as u32,
                        1 => i,
                        2 => n as u32 - i,
                        3 => (rng(&mut seed) % 4) as u32,
                        4 => 7,
                        5 => if i < n as u32 / 2 { i } else { n as u32 - i },
                        _ => (i % 16) * 1000 + (rng(&mut seed) % 3) as u32,
                    })
                    .collect();
                let mut want = v.clone();
                want.sort_unstable();
                let mut got = v.clone();
                sort_u32(&mut got);
                assert_eq!(got, want, "n {n} shape {shape}");

                // stable, on a key that ties: the payload shows the order
                let pairs: Vec<(u32, u32)> = v.iter().enumerate().map(|(i, &k)| (k % 10, i as u32)).collect();
                let mut want = pairs.clone();
                want.sort_by_key(|p| p.0);
                let mut got = pairs.clone();
                sort_by(&mut got, |a, b| a.0.cmp(&b.0));
                assert_eq!(got, want, "stable, n {n} shape {shape}");

                // elements that own memory come through the gather intact
                let mut texts: Vec<Vec<u8>> = v.iter().map(|k| k.to_string().into_bytes()).collect();
                let mut want = texts.clone();
                want.sort_unstable();
                sort(&mut texts);
                assert_eq!(texts, want, "texts, n {n} shape {shape}");
            }
        }
    }

    #[test]
    fn the_heapsort_fallback_sorts() {
        let mut seed = 42u64;
        let mut v: Vec<u32> = (0..5000).map(|_| rng(&mut seed) as u32).collect();
        let mut want = v.clone();
        want.sort_unstable();
        heap(&mut v, &mut |a: &u32, b: &u32| a.cmp(b));
        assert_eq!(v, want);
    }
}
