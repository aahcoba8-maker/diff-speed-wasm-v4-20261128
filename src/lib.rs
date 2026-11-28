// lib.rs — diff-speed v4 WASM core.
// Anchor-guided exact line diff. Mirrors the validated pure-JS reference
// implementation line for line in behaviour (same tokenisation, same Myers
// bounds and tie-break, same anchor certification, same patch layout), so
// its output is byte-identical to makefun-diff 1.0.0 for every input.
//
// A line is a byte range [start, end) into its text, end just past the
// trailing '\n' except for a bare last line. Two lines are equal only as
// the same bytes, the '\n' (or its absence) included.
//
// Pipeline per case: split lines -> common prefix/suffix -> unique-line
// anchors (LIS, runs of >=3 on one diagonal are solid) -> exact greedy
// Myers per gap segment -> patch (deletions before insertions per run,
// hunks of <=6 kept lines apart, 3 context lines).

#![no_std]
extern crate alloc;
use alloc::vec::Vec;
use core::arch::wasm32::*;
use core::alloc::{GlobalAlloc, Layout};

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // Trap (not loop) so a bug surfaces as a thrown error instead of a hang.
    core::arch::wasm32::unreachable()
}

// ------------------------------------------------------------------ memory
// Bump allocator over the single WASM linear memory. The host resets it
// per case (reset_heap). No growth during a run: the module is built with
// enough initial memory for the worst case (see build flags).
//
// The heap starts at a fixed 2 MiB: the linker places the 1 MiB stack
// first (--stack-first) followed by the small static data, so 2 MiB is
// safely above both. (__heap_base does not resolve to a usable address
// in this cdylib build — it reads as 0 — so a fixed base is used.)
const HEAP_BASE: usize = 2 * 1024 * 1024;
static mut HEAP: usize = HEAP_BASE;

#[inline]
fn heap_base() -> usize {
    HEAP_BASE
}

// Global allocator for Vec/String/format! — bumps from address 0.
struct Bump;
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align();
        let mut p = HEAP;
        p = (p + align - 1) & !(align - 1);
        HEAP = p + layout.size();
        p as *mut u8
    }
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let nl = Layout::from_size_align(new_size, layout.align()).unwrap();
        let np = self.alloc(nl);
        if !np.is_null() {
            core::ptr::copy_nonoverlapping(ptr, np, layout.size().min(new_size));
        }
        np
    }
}
#[global_allocator]
static ALLOCATOR: Bump = Bump;

// Host I/O buffers live at a fixed high region so they never collide with
// the bump heap (which starts at 0 and is reset per case).
const IO_BASE: usize = 32 * 1024 * 1024;
static mut IO_HEAP: usize = IO_BASE;

#[no_mangle]
pub extern "C" fn alloc(size: usize) -> *mut u8 {
    unsafe {
        let p = IO_HEAP;
        IO_HEAP += size;
        p as *mut u8
    }
}

#[no_mangle]
pub extern "C" fn reset_heap() {
    unsafe {
        HEAP = heap_base();
    }
}

// ------------------------------------------------------------------ hashing
// FxHash-style: process 8 bytes at a time, then the tail. Fast and good
// enough for line identity (equality is always confirmed by bytes).
const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
#[inline]
fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = SEED;
    let mut i = 0;
    while i + 8 <= b.len() {
        let w = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        h = (h.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        i += 8;
    }
    while i < b.len() {
        h = (h.rotate_left(5) ^ b[i] as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        i += 1;
    }
    h
}

// ------------------------------------------------------------------ lines
#[derive(Clone, Copy)]
struct Line {
    start: u32,
    end: u32,
    hash: u64,
}

// Split text into lines. Each line keeps its '\n' except a bare last line.
fn split_lines(text: &[u8]) -> Vec<Line> {
    let mut lines = Vec::new();
    if text.is_empty() {
        return lines;
    }
    let mut start = 0usize;
    // SIMD scan for '\n' in 16-byte lanes; fall back to scalar for the tail.
    let mut i = 0usize;
    let nl = u8x16_splat(b'\n');
    while i + 16 <= text.len() {
        let v = unsafe { v128_load(text.as_ptr().add(i) as *const v128) };
        let eq = u8x16_eq(v, nl);
        let mut mask = u8x16_bitmask(eq);
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            lines.push(Line {
                start: start as u32,
                end: (pos + 1) as u32,
                hash: 0,
            });
            start = pos + 1;
            mask &= mask - 1;
        }
        i += 16;
    }
    while i < text.len() {
        if text[i] == b'\n' {
            lines.push(Line {
                start: start as u32,
                end: (i + 1) as u32,
                hash: 0,
            });
            start = i + 1;
        }
        i += 1;
    }
    if start < text.len() {
        lines.push(Line {
            start: start as u32,
            end: text.len() as u32,
            hash: 0,
        });
    }
    for l in lines.iter_mut() {
        l.hash = hash_bytes(&text[l.start as usize..l.end as usize]);
    }
    lines
}

#[inline]
fn line_eq(a: &[u8], la: &Line, b: &[u8], lb: &Line) -> bool {
    la.hash == lb.hash
        && a[la.start as usize..la.end as usize] == b[lb.start as usize..lb.end as usize]
}

// Longest common prefix / suffix (in lines) of two line slices.
fn trim_common(a: &[u8], la: &[Line], b: &[u8], lb: &[Line]) -> (usize, usize) {
    let min = la.len().min(lb.len());
    let mut p = 0;
    while p < min && line_eq(a, &la[p], b, &lb[p]) {
        p += 1;
    }
    let mut s = 0;
    while s < min - p
        && line_eq(a, &la[la.len() - 1 - s], b, &lb[lb.len() - 1 - s])
    {
        s += 1;
    }
    (p, s)
}

// The anchor pass is done on (hash, index) pairs with byte confirmation
// in a second pass; to keep this module small we implement the unique-line
// search directly over the two line slices with a sort-free hash table
// keyed by hash, storing first index + count, and confirm unique matches
// by bytes before accepting them as anchors.

fn find_runs(
    a: &[u8],
    la: &[Line],
    a0: usize,
    a1: usize,
    b: &[u8],
    lb: &[Line],
    b0: usize,
    b1: usize,
) -> Vec<(u32, u32, u32)> {
    // Count occurrences in a and in b by hash.
    let na = a1 - a0;
    let nb = b1 - b0;
    // --- sort-based unique detection (deterministic, no hash-table bugs) ---
    // Build (hash, index) for a and b, sort by hash, then scan for
    // hash-groups of size 1 in both.
    let mut ha: Vec<(u64, u32)> = Vec::with_capacity(na);
    for i in 0..na {
        ha.push((la[a0 + i].hash, i as u32));
    }
    let mut hb: Vec<(u64, u32)> = Vec::with_capacity(nb);
    for j in 0..nb {
        hb.push((lb[b0 + j].hash, j as u32));
    }
    ha.sort_unstable_by_key(|x| x.0);
    hb.sort_unstable_by_key(|x| x.0);
    // Walk both sorted lists in lockstep to find hashes unique in both.
    let mut cand_i: Vec<u32> = Vec::new();
    let mut cand_j: Vec<u32> = Vec::new();
    let mut p = 0usize;
    let mut q = 0usize;
    while p < ha.len() && q < hb.len() {
        let h = ha[p].0;
        let h2 = hb[q].0;
        if h < h2 {
            // skip the whole a-group
            while p < ha.len() && ha[p].0 == h {
                p += 1;
            }
        } else if h2 < h {
            while q < hb.len() && hb[q].0 == h2 {
                q += 1;
            }
        } else {
            // same hash: count group sizes
            let p0 = p;
            while p < ha.len() && ha[p].0 == h {
                p += 1;
            }
            let q0 = q;
            while q < hb.len() && hb[q].0 == h {
                q += 1;
            }
            if p - p0 == 1 && q - q0 == 1 {
                let i = ha[p0].1;
                let j = hb[q0].1;
                // Confirm by bytes (a 64-bit hash collision would be a
                // false anchor; byte equality is the ground truth).
                let la_line = &la[a0 + i as usize];
                let lb_line = &lb[b0 + j as usize];
                if line_eq(a, la_line, b, lb_line) {
                    cand_i.push(i);
                    cand_j.push(j);
                }
            }
        }
    }
    // cand_i is not in i order (it follows hash order); sort pairs by i.
    let mut pairs: Vec<(u32, u32)> = cand_i.into_iter().zip(cand_j.into_iter()).collect();
    pairs.sort_unstable_by_key(|x| x.0);
    // LIS on j (i already increasing).
    let n = pairs.len();
    let mut tails: Vec<usize> = Vec::new();
    let mut prev: Vec<i32> = alloc::vec![-1; n];
    for k in 0..n {
        let j = pairs[k].1;
        let mut lo = 0usize;
        let mut hi = tails.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pairs[tails[mid]].1 < j {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 0 {
            prev[k] = tails[lo - 1] as i32;
        }
        if lo == tails.len() {
            tails.push(k);
        } else {
            tails[lo] = k;
        }
    }
    let mut lis: Vec<usize> = Vec::new();
    let mut k: i32 = if tails.is_empty() {
        -1
    } else {
        tails[tails.len() - 1] as i32
    };
    while k != -1 {
        lis.push(k as usize);
        k = prev[k as usize];
    }
    lis.reverse();
    // Certify runs of >=3 consecutive anchors stepping (i+1, j+1).
    let mut runs: Vec<(u32, u32, u32)> = Vec::new();
    let mut run_start = 0usize;
    for t in 1..=lis.len() {
        let cont = t < lis.len()
            && pairs[lis[t]].0 == pairs[lis[t - 1]].0 + 1
            && pairs[lis[t]].1 == pairs[lis[t - 1]].1 + 1;
        if !cont {
            let len = t - run_start;
            if len >= 3 {
                runs.push((
                    pairs[lis[run_start]].0,
                    pairs[lis[run_start]].1,
                    len as u32,
                ));
            }
            run_start = t;
        }
    }
    runs
}

// ------------------------------------------------------------------ ops
#[derive(Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Del,
    Ins,
}

struct Ops {
    runs: Vec<(Op, u32)>,
}

impl Ops {
    fn new() -> Self {
        Self { runs: Vec::new() }
    }
    fn add(&mut self, op: Op, count: u32) {
        if count == 0 {
            return;
        }
        if let Some(last) = self.runs.last_mut() {
            if last.0 == op {
                last.1 += count;
                return;
            }
        }
        self.runs.push((op, count));
    }
}

// Exact greedy Myers on a[a0..a1) vs b[b0..b1). Same rule as the reference:
// furthest reach per diagonal, a move past the end is no candidate, and
// on a tie in the reached point the deletion wins.
fn myers_segment(
    a: &[u8],
    la: &[Line],
    a0: usize,
    a1: usize,
    b: &[u8],
    lb: &[Line],
    b0: usize,
    b1: usize,
    ops: &mut Ops,
) {
    let n = a1 - a0;
    let m = b1 - b0;
    if n == 0 {
        if m > 0 {
            ops.add(Op::Ins, m as u32);
        }
        return;
    }
    if m == 0 {
        ops.add(Op::Del, n as u32);
        return;
    }
    let max = n + m;
    let width = 2 * max + 3;
    let off = max + 1;
    let mut v_prev: Vec<i32> = alloc::vec![-1; width];
    let mut v_cur: Vec<i32> = alloc::vec![-1; width];
    let mut hist: Vec<Vec<i32>> = Vec::new();
    // Depth 0: opening snake.
    let mut x: i32 = 0;
    let mut y: i32 = 0;
    while (x as usize) < n && (y as usize) < m
        && line_eq(a, &la[a0 + x as usize], b, &lb[b0 + y as usize])
    {
        x += 1;
        y += 1;
    }
    v_cur[off] = x;
    hist.push(v_cur[off..off + 1].to_vec());
    let mut d_found: i32 = -1;
    if (x as usize) >= n && (y as usize) >= m {
        d_found = 0;
    }
    core::mem::swap(&mut v_prev, &mut v_cur);
    let mut d: i32 = 1;
    while d <= max as i32 && d_found == -1 {
        let dd = d as usize;
        for v in v_cur.iter_mut().skip(off - dd).take(2 * dd + 1) {
            *v = -1;
        }
        let mut k: i32 = -d;
        while k <= d {
            let in_del = k - 1 >= -(d - 1) && k - 1 <= d - 1;
            let in_ins = k + 1 >= -(d - 1) && k + 1 <= d - 1;
            let v_del = if in_del {
                v_prev[(off as i32 + k - 1) as usize]
            } else {
                -1
            };
            let v_ins = if in_ins {
                v_prev[(off as i32 + k + 1) as usize]
            } else {
                -1
            };
            let can_remove = v_del != -1 && (v_del as usize) < n;
            let can_add = v_ins != -1 && (v_ins - k) as usize <= m;
            let by_del: i32 = if can_remove { v_del + 1 } else { -2 };
            let by_ins: i32 = if can_add { v_ins } else { -2 };
            if by_del < 0 && by_ins < 0 {
                v_cur[(off as i32 + k) as usize] = -1;
                k += 2;
                continue;
            }
            let mut xx: i32 = if by_del >= by_ins { by_del } else { by_ins };
            let mut yy: i32 = xx - k;
            while (xx as usize) < n && (yy as usize) < m
                && line_eq(a, &la[a0 + xx as usize], b, &lb[b0 + yy as usize])
            {
                xx += 1;
                yy += 1;
            }
            v_cur[(off as i32 + k) as usize] = xx;
            if (xx as usize) >= n && (yy as usize) >= m {
                d_found = d;
                break;
            }
            k += 2;
        }
        hist.push(v_cur[(off - dd)..(off + dd + 1)].to_vec());
        core::mem::swap(&mut v_prev, &mut v_cur);
        d += 1;
    }
    // Backtrack from (n, m).
    let mut rev: Vec<(Op, u32)> = Vec::new();
    let mut bx: i32 = n as i32;
    let mut by: i32 = m as i32;
    let mut dd = d_found;
    while dd > 0 {
        let k = bx - by;
        let row = &hist[(dd - 1) as usize];
        let idx = |kk: i32| -> i32 { kk + (dd - 1) };
        let v_del = if k - 1 >= -(dd - 1) && k - 1 <= dd - 1 {
            row[idx(k - 1) as usize]
        } else {
            -1
        };
        let v_ins = if k + 1 >= -(dd - 1) && k + 1 <= dd - 1 {
            row[idx(k + 1) as usize]
        } else {
            -1
        };
        let can_remove = v_del != -1 && (v_del as usize) < n;
        let can_add = v_ins != -1 && (v_ins - k) as usize <= m;
        let by_del: i32 = if can_remove { v_del + 1 } else { -2 };
        let by_ins: i32 = if can_add { v_ins } else { -2 };
        let is_del = by_del >= by_ins;
        let prev_x: i32 = if is_del { v_del } else { v_ins };
        let prev_k: i32 = if is_del { k - 1 } else { k + 1 };
        let prev_y: i32 = prev_x - prev_k;
        let step_x: i32 = prev_x + if is_del { 1 } else { 0 };
        let snake = bx - step_x;
        if snake > 0 {
            rev.push((Op::Eq, snake as u32));
        }
        rev.push((if is_del { Op::Del } else { Op::Ins }, 1));
        bx = prev_x;
        by = prev_y;
        dd -= 1;
    }
    if bx > 0 {
        rev.push((Op::Eq, bx as u32));
    }
    for (op, c) in rev.iter().rev() {
        ops.add(*op, *c);
    }
}

fn diff_middle(
    a: &[u8],
    la: &[Line],
    a0: usize,
    a1: usize,
    b: &[u8],
    lb: &[Line],
    b0: usize,
    b1: usize,
    ops: &mut Ops,
) {
    let n = a1 - a0;
    let m = b1 - b0;
    if n == 0 {
        if m > 0 {
            ops.add(Op::Ins, m as u32);
        }
        return;
    }
    if m == 0 {
        ops.add(Op::Del, n as u32);
        return;
    }
    let runs = find_runs(a, la, a0, a1, b, lb, b0, b1);
    let mut ca = a0;
    let mut cb = b0;
    for (ri, rj, len) in runs {
        myers_segment(a, la, ca, a0 + ri as usize, b, lb, cb, b0 + rj as usize, ops);
        ops.add(Op::Eq, len);
        ca = a0 + ri as usize + len as usize;
        cb = b0 + rj as usize + len as usize;
    }
    myers_segment(a, la, ca, a1, b, lb, cb, b1, ops);
}

// ------------------------------------------------------------------ patch
fn normalize_runs(runs: &[(Op, u32)]) -> Vec<(Op, u32)> {
    let mut out: Vec<(Op, u32)> = Vec::new();
    let mut dels: u32 = 0;
    let mut ins: u32 = 0;
    let flush = |out: &mut Vec<(Op, u32)>, dels: &mut u32, ins: &mut u32| {
        if *dels > 0 {
            out.push((Op::Del, *dels));
        }
        if *ins > 0 {
            out.push((Op::Ins, *ins));
        }
        *dels = 0;
        *ins = 0;
    };
    for (op, count) in runs {
        match op {
            Op::Eq => {
                flush(&mut out, &mut dels, &mut ins);
                out.push((Op::Eq, *count));
            }
            Op::Del => dels += *count,
            Op::Ins => ins += *count,
        }
    }
    flush(&mut out, &mut dels, &mut ins);
    out
}

fn written(out: &mut Vec<u8>, op: u8, text: &[u8], line: &Line) {
    out.push(op);
    out.extend_from_slice(&text[line.start as usize..line.end as usize]);
    if !text[line.end as usize - 1..line.end as usize].ends_with(b"\n") {
        out.push(b'\n');
        out.extend_from_slice(b"%\n");
    }
}

fn format_patch(a: &[u8], la: &[Line], b: &[u8], lb: &[Line], runs_in: &[(Op, u32)]) -> Vec<u8> {
    let runs = normalize_runs(runs_in);
    let r = runs.len();
    let mut old_pref: Vec<u32> = Vec::with_capacity(r + 1);
    let mut new_pref: Vec<u32> = Vec::with_capacity(r + 1);
    old_pref.push(0);
    new_pref.push(0);
    let mut deleted: u32 = 0;
    let mut inserted: u32 = 0;
    for (op, count) in &runs {
        let o = old_pref[old_pref.len() - 1] + if *op == Op::Ins { 0 } else { *count };
        let nw = new_pref[new_pref.len() - 1] + if *op == Op::Del { 0 } else { *count };
        old_pref.push(o);
        new_pref.push(nw);
        if *op == Op::Del {
            deleted += *count;
        } else if *op == Op::Ins {
            inserted += *count;
        }
    }
    // Group change regions into hunks (gap <= 6 kept lines merges).
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < r {
        if runs[idx].0 == Op::Eq {
            idx += 1;
            continue;
        }
        let mut he = idx;
        loop {
            let mut k = he;
            while k < r && runs[k].0 != Op::Eq {
                k += 1;
            }
            if k >= r {
                he = k;
                break;
            }
            let gap = runs[k].1;
            let mut k2 = k + 1;
            while k2 < r && runs[k2].0 == Op::Eq {
                k2 += 1;
            }
            if k2 >= r {
                he = k;
                break;
            }
            if gap <= 6 {
                he = k2;
                continue;
            }
            he = k;
            break;
        }
        hunks.push((idx, he));
        idx = he;
    }
    let mut out: Vec<u8> = Vec::new();
    let header = alloc::format!(
        "makefun-diff/1 old={} new={} hunks={} deleted={} inserted={}\n",
        la.len(),
        lb.len(),
        hunks.len(),
        deleted,
        inserted
    );
    out.extend_from_slice(header.as_bytes());
    for (hs, he) in hunks {
        let ctx_before = if hs > 0 && runs[hs - 1].0 == Op::Eq {
            runs[hs - 1].1.min(3)
        } else {
            0
        };
        let ctx_after = if he < r && runs[he].0 == Op::Eq {
            runs[he].1.min(3)
        } else {
            0
        };
        let start_a = old_pref[hs] - ctx_before;
        let start_b = new_pref[hs] - ctx_before;
        let old_len = ctx_before + (old_pref[he] - old_pref[hs]) + ctx_after;
        let new_len = ctx_before + (new_pref[he] - new_pref[hs]) + ctx_after;
        let hh = alloc::format!("@ {} {} {} {}\n", start_a + 1, old_len, start_b + 1, new_len);
        out.extend_from_slice(hh.as_bytes());
        for t in 0..ctx_before {
            written(&mut out, b'=', a, &la[(start_a + t) as usize]);
        }
        let mut oa = old_pref[hs];
        let mut ob = new_pref[hs];
        for t in hs..he {
            let (op, count) = runs[t];
            match op {
                Op::Eq => {
                    for u in 0..count {
                        written(&mut out, b'=', a, &la[(oa + u) as usize]);
                    }
                    oa += count;
                    ob += count;
                }
                Op::Del => {
                    for u in 0..count {
                        written(&mut out, b'-', a, &la[(oa + u) as usize]);
                    }
                    oa += count;
                }
                Op::Ins => {
                    for u in 0..count {
                        written(&mut out, b'+', b, &lb[(ob + u) as usize]);
                    }
                    ob += count;
                }
            }
        }
        for t in 0..ctx_after {
            written(&mut out, b'=', a, &la[(old_pref[he] + t) as usize]);
        }
    }
    out
}

// ------------------------------------------------------------------ entry
// diff_utf8(old_ptr, old_len, new_ptr, new_len, out_ptr) -> out_len.
// The caller provides the output buffer (capacity >= old_len + new_len +
// slack); the patch never exceeds a small multiple of the inputs.
#[no_mangle]
pub extern "C" fn diff_utf8(
    old_ptr: *const u8,
    old_len: usize,
    new_ptr: *const u8,
    new_len: usize,
    out_ptr: *mut u8,
) -> usize {
    unsafe { HEAP = heap_base(); }
    let old = unsafe { core::slice::from_raw_parts(old_ptr, old_len) };
    let new = unsafe { core::slice::from_raw_parts(new_ptr, new_len) };
    let la = split_lines(old);
    let lb = split_lines(new);
    let mut ops = Ops::new();
    let (p, s) = trim_common(old, &la, new, &lb);
    if p > 0 {
        ops.add(Op::Eq, p as u32);
    }
    diff_middle(
        old,
        &la,
        p,
        la.len() - s,
        new,
        &lb,
        p,
        lb.len() - s,
        &mut ops,
    );
    if s > 0 {
        ops.add(Op::Eq, s as u32);
    }
    let patch = format_patch(old, &la, new, &lb, &ops.runs);
    unsafe {
        core::ptr::copy_nonoverlapping(patch.as_ptr(), out_ptr, patch.len());
    }
    patch.len()
}

// A tiny self-check entry used by the host harness (not part of scoring).
#[no_mangle]
pub extern "C" fn version() -> u32 {
    4
}

#[no_mangle]
pub extern "C" fn heap_base_debug() -> usize {
    heap_base()
}
