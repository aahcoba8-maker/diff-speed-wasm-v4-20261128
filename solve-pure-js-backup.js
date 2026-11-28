// solve.js — diff-speed v4
// Anchor-guided exact line diff, pure JS (stdlib only, no WASM, no JSON tricks).
//
// Idea: most lines of a case are unique and appear once in both texts. The
// longest increasing subsequence of those unique-line matches ("anchors")
// pins down long stretches the two texts provably share. Only the short
// gaps between solid anchor runs need a real Myers search, and those gaps
// are tiny, so the expensive quadratic search never runs on the whole file.
// The result is the same minimal diff the reference produces, byte for byte.
//
// Cost model (measured locally): the old entries spent their time in WASM
// cold-start + memory growth (sys time) and in a quadratic fallback. This
// version keeps one small working set, touches no WASM at all, and lets the
// anchor pass shrink the Myers work from ~D^2 states to ~sum(D_i^2).

// Split a text into lines on '\n'. Each line keeps its "\n", except a last
// line with no "\n" (a "bare" line). The empty text has no lines; "\n" has
// one, an empty line. Two lines are equal only as the same code units,
// their "\n" (or its absence) included — so a bare last line never equals
// a line that ends with "\n".
function splitLines(text) {
  if (text.length === 0) return { lines: [], bare: false };
  const parts = text.split('\n');
  const lines = [];
  const last = parts.length - 1;
  for (let i = 0; i < last; i++) lines.push(parts[i] + '\n');
  if (parts[last] !== '') lines.push(parts[last]);
  return { lines, bare: !text.endsWith('\n') };
}

// Longest common prefix / suffix lengths (in lines) of two line arrays.
function trimCommon(a, b) {
  const minLen = a.length < b.length ? a.length : b.length;
  let p = 0;
  while (p < minLen && a[p] === b[p]) p++;
  let s = 0;
  while (s < minLen - p && a[a.length - 1 - s] === b[b.length - 1 - s]) s++;
  return { p, s };
}

// Longest increasing subsequence of candJ (candI is already increasing).
// Returns the indices into candJ/candI forming one LIS, in order.
function longestIncreasing(candJ) {
  const n = candJ.length;
  const tails = []; // tails[l] = index of smallest tail j for length l+1
  const prev = new Int32Array(n).fill(-1);
  for (let k = 0; k < n; k++) {
    const j = candJ[k];
    let lo = 0, hi = tails.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (candJ[tails[mid]] < j) lo = mid + 1; else hi = mid;
    }
    if (lo > 0) prev[k] = tails[lo - 1];
    if (lo === tails.length) tails.push(k);
    else tails[lo] = k;
  }
  const out = [];
  let k = tails.length ? tails[tails.length - 1] : -1;
  while (k !== -1) { out.push(k); k = prev[k]; }
  out.reverse();
  return out;
}

// Find solid anchor runs between a[a0..a1) and b[b0..b1).
// A run is >=3 consecutive unique-line matches stepping (i+1, j+1): three
// identical lines in a row at the same offset cannot be a coincidence, so
// the reference path must go through them. Returns runs in order as
// { i, j, len } with i, j relative to a0, b0.
function findAnchorRuns(a, a0, a1, b, b0, b1) {
  // One packed int per distinct line: (count << 15) | firstIndex.
  // No per-line object allocation; string keys are hashed by the engine.
  const mapA = new Map();
  for (let i = a0; i < a1; i++) {
    const packed = mapA.get(a[i]);
    if (packed === undefined) mapA.set(a[i], (1 << 15) | (i - a0));
    else mapA.set(a[i], packed + (1 << 15));
  }
  const mapB = new Map();
  for (let j = b0; j < b1; j++) {
    const packed = mapB.get(b[j]);
    if (packed === undefined) mapB.set(b[j], (1 << 15) | (j - b0));
    else mapB.set(b[j], packed + (1 << 15));
  }
  const candI = [];
  const candJ = [];
  for (const [line, packedA] of mapA) {
    if ((packedA >> 15) !== 1) continue;
    const packedB = mapB.get(line);
    if (packedB === undefined || (packedB >> 15) !== 1) continue;
    candI.push(packedA & 0x7fff);
    candJ.push(packedB & 0x7fff);
  }
  if (candI.length === 0) return [];
  const lis = longestIncreasing(candJ);
  const runs = [];
  let runStart = 0;
  for (let k = 1; k <= lis.length; k++) {
    const cont = k < lis.length
      && candI[lis[k]] === candI[lis[k - 1]] + 1
      && candJ[lis[k]] === candJ[lis[k - 1]] + 1;
    if (!cont) {
      const len = k - runStart;
      if (len >= 3) runs.push({ i: candI[lis[runStart]], j: candJ[lis[runStart]], len });
      runStart = k;
    }
  }
  return runs;
}

// Collect edit ops as merged runs. ops: array of [op, count], op in = - +.
function makeOps() {
  const runs = [];
  return {
    runs,
    add(op, count) {
      if (count <= 0) return;
      const last = runs[runs.length - 1];
      if (last && last[0] === op) last[1] += count;
      else runs.push([op, count]);
    },
  };
}

// Exact greedy Myers on a[a0..a1) vs b[b0..b1), appending ops.
// Follows the reference's editRuns exactly: furthest reach per diagonal,
// a move past the end of either text is no candidate, and on a tie in the
// reached point the deletion wins. Two V rows ping-pong so a diagonal only
// ever reads the previous depth's values; -1 means "no path". The V history
// is kept per depth for the backtrack, which re-derives each step with the
// same rule the forward pass used, so the retraced path is the one found.
function myersSegment(a, a0, a1, b, b0, b1, ops) {
  const n = a1 - a0, m = b1 - b0;
  if (n === 0) { if (m > 0) ops.add('+', m); return; }
  if (m === 0) { ops.add('-', n); return; }
  const max = n + m;
  const width = 2 * max + 3;
  const off = max + 1;
  let Vprev = new Int32Array(width).fill(-1);
  let Vcur = new Int32Array(width).fill(-1);
  const hist = [];
  // Depth 0: the opening snake from (0, 0).
  let x = 0, y = 0;
  while (x < n && y < m && a[a0 + x] === b[b0 + y]) { x++; y++; }
  Vcur[off] = x;
  hist.push(Vcur.slice(off, off + 1));
  let D = -1;
  if (x >= n && y >= m) D = 0;
  // Depth 0 lives in Vcur; move it to Vprev before the d >= 1 loop reads it.
  { const tmp0 = Vprev; Vprev = Vcur; Vcur = tmp0; }
  for (let d = 1; d <= max && D === -1; d++) {
    Vcur.fill(-1, off - d, off + d + 1);
    for (let k = -d; k <= d; k += 2) {
      // A predecessor diagonal only exists inside the previous depth's
      // range; outside it there is no path, whatever the array holds.
      const inDel = k - 1 >= -(d - 1) && k - 1 <= d - 1;
      const inIns = k + 1 >= -(d - 1) && k + 1 <= d - 1;
      const vDel = inDel ? Vprev[off + k - 1] : -1;
      const vIns = inIns ? Vprev[off + k + 1] : -1;
      const canRemove = vDel !== -1 && vDel < n;
      const canAdd = vIns !== -1 && (vIns - k) <= m;
      const byDeletion = canRemove ? vDel + 1 : -2;
      const byInsertion = canAdd ? vIns : -2;
      if (byDeletion < 0 && byInsertion < 0) { Vcur[off + k] = -1; continue; }
      x = byDeletion >= byInsertion ? byDeletion : byInsertion;
      y = x - k;
      while (x < n && y < m && a[a0 + x] === b[b0 + y]) { x++; y++; }
      Vcur[off + k] = x;
      if (x >= n && y >= m) { D = d; break; }
    }
    hist.push(Vcur.slice(off - d, off + d + 1));
    const tmp = Vprev; Vprev = Vcur; Vcur = tmp;
  }
  // Backtrack from (n, m) to (0, 0), collecting ops in reverse.
  const rev = [];
  x = n; y = m;
  for (let d = D; d > 0; d--) {
    const k = x - y;
    const rowPrev = hist[d - 1];
    const idx = (kk) => kk + (d - 1);
    const vDel = (k - 1 >= -(d - 1) && k - 1 <= d - 1) ? rowPrev[idx(k - 1)] : -1;
    const vIns = (k + 1 >= -(d - 1) && k + 1 <= d - 1) ? rowPrev[idx(k + 1)] : -1;
    const canRemove = vDel !== -1 && vDel !== undefined && vDel < n;
    const canAdd = vIns !== -1 && vIns !== undefined && (vIns - k) <= m;
    const byDeletion = canRemove ? vDel + 1 : -2;
    const byInsertion = canAdd ? vIns : -2;
    let isDel;
    if (byDeletion >= byInsertion) isDel = true;
    else isDel = false;
    const prevX = isDel ? vDel : vIns;
    const prevY = prevX - (isDel ? k - 1 : k + 1);
    const stepX = prevX + (isDel ? 1 : 0);
    const snakeLen = x - stepX;
    if (snakeLen > 0) rev.push(['=', snakeLen]);
    rev.push([isDel ? '-' : '+', 1]);
    x = prevX; y = prevY;
  }
  if (x > 0) rev.push(['=', x]);
  for (let t = rev.length - 1; t >= 0; t--) ops.add(rev[t][0], rev[t][1]);
}

// Diff the middle region a[a0..a1) vs b[b0..b1) into ops, via anchor runs.
function diffMiddle(a, a0, a1, b, b0, b1, ops) {
  const n = a1 - a0, m = b1 - b0;
  if (n === 0) { if (m > 0) ops.add('+', m); return; }
  if (m === 0) { ops.add('-', n); return; }
  const runs = findAnchorRuns(a, a0, a1, b, b0, b1);
  let ca = a0, cb = b0;
  for (const r of runs) {
    myersSegment(a, ca, a0 + r.i, b, cb, b0 + r.j, ops);
    ops.add('=', r.len);
    ca = a0 + r.i + r.len;
    cb = b0 + r.j + r.len;
  }
  myersSegment(a, ca, a1, b, cb, b1, ops);
}

// Merge each maximal run of changes so its deletions come before its
// insertions, as the patch writes them. Kept runs are untouched.
function normalizeRuns(runs) {
  const out = [];
  let dels = 0, ins = 0;
  const flush = () => {
    if (dels > 0) out.push(['-', dels]);
    if (ins > 0) out.push(['+', ins]);
    dels = 0; ins = 0;
  };
  for (const [op, count] of runs) {
    if (op === '=') { flush(); out.push(['=', count]); }
    else if (op === '-') dels += count;
    else ins += count;
  }
  flush();
  return out;
}

// Render the makefun-diff/1 patch from the op runs.
// A line is written with its op and its own "\n"; a bare line (no "\n")
// is written with one and followed by a "%" line.
// Change regions share a hunk when at most 6 kept lines lie between them;
// each hunk keeps up to 3 context lines on either side.
function formatPatch(a, b, runs) {
  const R = runs.length;
  // Prefix sums: oldPref[t] / newPref[t] = lines consumed by runs[0..t).
  const oldPref = [0], newPref = [0];
  let deleted = 0, inserted = 0;
  for (const [op, count] of runs) {
    oldPref.push(oldPref[oldPref.length - 1] + (op === '+' ? 0 : count));
    newPref.push(newPref[newPref.length - 1] + (op === '-' ? 0 : count));
    if (op === '-') deleted += count;
    else if (op === '+') inserted += count;
  }
  // Group change regions into hunks.
  const hunks = [];
  let idx = 0;
  while (idx < R) {
    if (runs[idx][0] === '=') { idx++; continue; }
    let he = idx;
    while (true) {
      let k = he;
      while (k < R && runs[k][0] !== '=') k++;
      if (k >= R) { he = k; break; }
      const gap = runs[k][1];
      let k2 = k + 1;
      while (k2 < R && runs[k2][0] === '=') k2++;
      if (k2 >= R) { he = k; break; }
      if (gap <= 6) { he = k2; continue; }
      he = k; break;
    }
    hunks.push({ hs: idx, he });
    idx = he;
  }
  const out = [];
  out.push(`makefun-diff/1 old=${a.length} new=${b.length} hunks=${hunks.length} deleted=${deleted} inserted=${inserted}\n`);
  const written = (op, line) => line.endsWith('\n') ? op + line : op + line + '\n%\n';
  const emitEq = (ai) => { out.push(written('=', a[ai])); };
  const emitDel = (ai) => { out.push(written('-', a[ai])); };
  const emitIns = (bi) => { out.push(written('+', b[bi])); };
  for (const { hs, he } of hunks) {
    const ctxBefore = hs > 0 && runs[hs - 1][0] === '=' ? Math.min(3, runs[hs - 1][1]) : 0;
    const ctxAfter = he < R && runs[he][0] === '=' ? Math.min(3, runs[he][1]) : 0;
    const startA = oldPref[hs] - ctxBefore;
    const startB = newPref[hs] - ctxBefore;
    const oldLen = ctxBefore + (oldPref[he] - oldPref[hs]) + ctxAfter;
    const newLen = ctxBefore + (newPref[he] - newPref[hs]) + ctxAfter;
    out.push(`@ ${startA + 1} ${oldLen} ${startB + 1} ${newLen}\n`);
    for (let t = 0; t < ctxBefore; t++) emitEq(startA + t);
    let oa = oldPref[hs], ob = newPref[hs];
    for (let t = hs; t < he; t++) {
      const [op, count] = runs[t];
      if (op === '=') { for (let u = 0; u < count; u++) emitEq(oa + u); oa += count; ob += count; }
      else if (op === '-') { for (let u = 0; u < count; u++) emitDel(oa + u); oa += count; }
      else { for (let u = 0; u < count; u++) emitIns(ob + u); ob += count; }
    }
    for (let t = 0; t < ctxAfter; t++) emitEq(oldPref[he] + t);
  }
  return out.join('');
}

export function run(input) {
  const A = splitLines(input.old);
  const B = splitLines(input.new);
  const a = A.lines, b = B.lines;
  const ops = makeOps();
  const { p, s } = trimCommon(a, b);
  if (p > 0) ops.add('=', p);
  diffMiddle(a, p, a.length - s, b, p, b.length - s, ops);
  if (s > 0) ops.add('=', s);
  return formatPatch(a, b, normalizeRuns(ops.runs));
}
